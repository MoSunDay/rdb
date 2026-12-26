//! Additional SQL write tests (split from `write_tests.rs` in `20-4`).

use super::*;

#[tokio::test]
async fn txn_commit_flushes_and_rollback_discards() {
    let shared = setup().await;
    exec(&shared, "INSERT INTO t (id, v) VALUES (1, 'one')").await;

    // commit path: staged writes become one committed batch
    let mut sess = SqlSession {
        txn: Some(crate::sql::tx::begin(&shared.sql_ts)),
        ..Default::default()
    };
    write_in(
        &shared,
        &mut sess,
        parse_statement("INSERT INTO t (id, v) VALUES (2, 'two')").unwrap(),
    )
    .await
    .unwrap();
    crate::sql::tx::commit(&shared, sess.txn.take().unwrap())
        .await
        .unwrap();
    let (_, got) = rows(&shared, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(got, vec![vec![Value::Int(1)], vec![Value::Int(2)]]);

    // rollback path: staged writes vanish
    let mut sess = SqlSession {
        txn: Some(crate::sql::tx::begin(&shared.sql_ts)),
        ..Default::default()
    };
    write_in(
        &shared,
        &mut sess,
        parse_statement("DELETE FROM t").unwrap(),
    )
    .await
    .unwrap();
    crate::sql::tx::rollback(&shared.sql_ts, sess.txn.take().unwrap());
    let (_, after) = rows(&shared, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(after.len(), 2, "rollback discarded the staged delete");
}

#[tokio::test]
async fn temporal_columns_coerce_strings_and_reject_garbage() {
    let shared = setup().await;
    ddl::run(
        &shared,
        parse_statement(
            "CREATE TABLE ev (id BIGINT PRIMARY KEY, d DATE NOT NULL, ts DATETIME NULL)",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert!(matches!(
        exec(
            &shared,
            "INSERT INTO ev (id, d, ts) VALUES (1, '2024-02-29', '2024-02-29 12:13:14')"
        )
        .await,
        ExecOutcome::Affected(1)
    ));
    // typed literals and compact ints land in the same domain
    exec(
        &shared,
        "INSERT INTO ev (id, d, ts) VALUES (2, DATE '2024-03-01', 20240301121314)",
    )
    .await;
    let (_, got) = rows(&shared, "SELECT d, ts FROM ev ORDER BY id").await;
    assert_eq!(got[0][0], Value::Date(19_782));
    assert_eq!(
        got[0][1],
        Value::DateTime(19_782 * crate::sql::temporal::MICROS_PER_DAY + 43_994_000_000)
    );
    assert_eq!(got[1][0], Value::Date(19_783));
    // unparsable strings error loudly instead of storing garbage
    let err = write(
        &shared,
        parse_statement("INSERT INTO ev (id, d) VALUES (3, '2024-02-30')").unwrap(),
    )
    .await
    .unwrap_err();
    assert!(err.msg.contains("Incorrect DATE value"), "{err}");
    // UPDATE coerces through the same path
    exec(
        &shared,
        "UPDATE ev SET ts = '2024-03-05 01:02:03' WHERE id = 1",
    )
    .await;
    let (_, got) = rows(&shared, "SELECT ts FROM ev WHERE id = 1").await;
    assert_eq!(
        got[0][0],
        Value::DateTime(19_787 * crate::sql::temporal::MICROS_PER_DAY + 3_723_000_000)
    );
    // MIN/MAX keep the argument's temporal type (no numeric widening)
    let (meta, got) = rows(&shared, "SELECT MIN(d), MAX(d) FROM ev").await;
    assert_eq!(meta[0].sql_type, crate::sql::storage::schema::SqlType::Date);
    assert_eq!(got[0], vec![Value::Date(19_782), Value::Date(19_783)]);
}

#[tokio::test]
async fn date_primary_key_round_trips_through_row_codec() {
    let shared = setup().await;
    ddl::run(
        &shared,
        parse_statement("CREATE TABLE day (d DATE PRIMARY KEY, n INT)").unwrap(),
    )
    .await
    .unwrap();
    assert!(matches!(
        exec(&shared, "INSERT INTO day VALUES ('2024-02-29', 1)").await,
        ExecOutcome::Affected(1)
    ));
    // the physical key encodes the Date pk; the row decodes back typed
    let schema = catalog::lookup(&shared, "day").unwrap().unwrap();
    let key = row::pk_encode(&Value::Date(19_782)).unwrap();
    let raw = newest_raw(&shared, &schema, &key).expect("version present");
    let (_, vals) = row::decode_version(&schema, &raw).unwrap();
    assert_eq!(vals, vec![Value::Date(19_782), Value::Int(1)]);
    // pk UPDATE through a date-string assignment moves the row
    assert!(matches!(
        exec(
            &shared,
            "UPDATE day SET d = '2024-03-01' WHERE d = '2024-02-29'"
        )
        .await,
        ExecOutcome::Affected(1)
    ));
    let (_, got) = rows(&shared, "SELECT d, n FROM day").await;
    assert_eq!(got, vec![vec![Value::Date(19_783), Value::Int(1)]]);
}

/// StarRocks PRIMARY KEY model: autocommit INSERT is an UPSERT. A
/// re-inserted pk replaces its row (no duplicate error, one visible
/// version), and index maintenance must see a REPLACE -- without the
/// old-side recovery the second statement would (a) fail the unique
/// check on 'red' and (b) leak a stale entry on any accepted write.
#[tokio::test]
async fn pk_model_insert_upserts_and_moves_unique_entries() {
    let shared = setup().await;
    ddl::run(
        &shared,
        parse_statement(
            "CREATE TABLE up (k INT NOT NULL, v VARCHAR(8) NULL) \
             PRIMARY KEY(k) DISTRIBUTED BY HASH(k) BUCKETS 3",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    ddl::run(
        &shared,
        parse_statement("CREATE UNIQUE INDEX uv ON up (v)").unwrap(),
    )
    .await
    .unwrap();

    exec(&shared, "INSERT INTO up (k, v) VALUES (1, 'red')").await;
    exec(
        &shared,
        "INSERT INTO up (k, v) VALUES (1, 'blue'), (2, 'red')",
    )
    .await;

    let (_, got) = rows(&shared, "SELECT k, v FROM up ORDER BY k").await;
    assert_eq!(got.len(), 2, "one visible row per pk after upsert");
    assert_eq!(got[0], vec![Value::Int(1), Value::Str("blue".into())]);

    let schema = catalog::lookup(&shared, "up").unwrap().unwrap();
    let uv = index::IndexRef::of(&schema.indexes[0]);
    let owners = index::lookup_pks(&shared.store, &schema, &uv, &Value::Str("red".into())).unwrap();
    assert_eq!(
        owners,
        vec![row::pk_encode(&Value::Int(2)).unwrap()],
        "'red' moved to pk 2; no stale owner left behind"
    );
}

/// Same upsert semantics through a transaction: two staged INSERTs of
/// one pk collapse to the last value and COMMIT indexes only it.
#[tokio::test]
async fn pk_model_txn_stages_collapse_at_commit() {
    let shared = setup().await;
    ddl::run(
        &shared,
        parse_statement(
            "CREATE TABLE upt (k INT NOT NULL, v VARCHAR(8) NULL) \
             PRIMARY KEY(k) DISTRIBUTED BY HASH(k)",
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let mut sess = SqlSession {
        txn: Some(crate::sql::tx::begin(&shared.sql_ts)),
        ..Default::default()
    };
    write_in(
        &shared,
        &mut sess,
        parse_statement("INSERT INTO upt (k, v) VALUES (1, 'a')").unwrap(),
    )
    .await
    .unwrap();
    write_in(
        &shared,
        &mut sess,
        parse_statement("INSERT INTO upt (k, v) VALUES (1, 'b')").unwrap(),
    )
    .await
    .unwrap();
    crate::sql::tx::commit(&shared, sess.txn.take().unwrap())
        .await
        .unwrap();

    let (_, got) = rows(&shared, "SELECT k, v FROM upt").await;
    assert_eq!(got, vec![vec![Value::Int(1), Value::Str("b".into())]]);
}

/// CREATE UNIQUE INDEX must actually backfill: rows that predate the
/// index get entries, so a later duplicate INSERT is rejected and a
/// distinct one lands. Guards the catalog_txn refactor, where the
/// backfill was skipped because an applied plan's drained `mutations`
/// looked exactly like an IF NOT EXISTS no-op.
#[tokio::test]
async fn create_unique_index_backfills_and_enforces_on_insert() {
    let shared = setup().await;
    assert!(matches!(
        exec(&shared, "INSERT INTO t (id, v) VALUES (1, 'a'), (2, 'b')").await,
        ExecOutcome::Affected(2)
    ));
    ddl::run(
        &shared,
        parse_statement("CREATE UNIQUE INDEX uv ON t (v)").unwrap(),
    )
    .await
    .unwrap();

    // The pre-existing rows are reachable through the new index.
    let schema = catalog::lookup(&shared, "t").unwrap().unwrap();
    let uv = index::IndexRef::of(&schema.indexes[0]);
    let owners = index::lookup_pks(&shared.store, &schema, &uv, &Value::Str("a".into())).unwrap();
    assert_eq!(
        owners,
        vec![row::pk_encode(&Value::Int(1)).unwrap()],
        "backfilled entry for the pre-index row"
    );

    // ... so a duplicate of 'a' is rejected, not silently accepted.
    let err = write(
        &shared,
        parse_statement("INSERT INTO t (id, v) VALUES (9, 'a')").unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::DupEntry);
    assert!(err.msg.contains("Duplicate entry"), "{}", err.msg);

    // A distinct value is accepted and owned by its row.
    assert!(matches!(
        exec(&shared, "INSERT INTO t (id, v) VALUES (9, 'c')").await,
        ExecOutcome::Affected(1)
    ));
    let owners = index::lookup_pks(&shared.store, &schema, &uv, &Value::Str("c".into())).unwrap();
    assert_eq!(owners, vec![row::pk_encode(&Value::Int(9)).unwrap()]);
}

#[tokio::test]
async fn insert_coerces_vector_literals_and_dimension_gate() {
    let shared = testutil::shared_with(testutil::test_config());
    ddl::run(
        &shared,
        parse_statement("CREATE TABLE vt (id BIGINT PRIMARY KEY, e VECTOR(3) NULL)").unwrap(),
    )
    .await
    .unwrap();
    // The '[e,e,...]' literal coerces (whitespace tolerated).
    assert!(matches!(
        exec(&shared, "INSERT INTO vt (id, e) VALUES (1, '[1, 2.5, -3]')").await,
        ExecOutcome::Affected(1)
    ));
    // Dimension mismatch and a malformed literal are loud WrongValues.
    for sql in [
        "INSERT INTO vt (id, e) VALUES (2, '[1,2]')",
        "INSERT INTO vt (id, e) VALUES (3, 'not a vector')",
        "INSERT INTO vt (id, e) VALUES (4, 7)",
    ] {
        let e = write(&shared, parse_statement(sql).unwrap())
            .await
            .unwrap_err();
        assert!(
            e.code == crate::sql::parse::error::ErrorCode::WrongValue
                || e.code == crate::sql::parse::error::ErrorCode::WrongValueCount,
            "{sql}: {e}"
        );
    }
    // The stored payload round trips through the physical version.
    let schema = catalog::lookup(&shared, "vt").unwrap().unwrap();
    let key = row::pk_encode(&Value::Int(1)).unwrap();
    let raw = newest_raw(&shared, &schema, &key).expect("version present");
    let (_, vals) = row::decode_version(&schema, &raw).unwrap();
    assert_eq!(
        vals,
        vec![Value::Int(1), Value::Vector(vec![1.0, 2.5, -3.0])]
    );
}
