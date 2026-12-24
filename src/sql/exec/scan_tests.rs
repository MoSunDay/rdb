//! Unit tests for [`crate::sql::exec::scan`] (kept in a sibling file so
//! scan.rs stays under the 400-line budget for new files).

use super::*;
use crate::sql::exec::relation::CteScope;
use crate::sql::exec::scan::{visible_versions_intervals, visible_versions_walk};
use crate::sql::storage::schema::{ColumnDef, Engine, KeyModel};
use crate::state::testutil;

fn schema(id: u32, name: &str) -> TableSchema {
    TableSchema {
        id,
        name: name.to_string(),
        columns: vec![
            ColumnDef {
                name: "id".into(),
                sql_type: SqlType::Int,
                nullable: false,
                default: None,
            },
            ColumnDef {
                name: "v".into(),
                sql_type: SqlType::VarChar,
                nullable: true,
                default: None,
            },
        ],
        pk: vec!["id".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: vec![],
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    }
}

fn shared() -> Shared {
    testutil::shared_with(testutil::test_config())
}

fn seed_catalog(shared: &Shared, schema: &TableSchema) {
    shared.raft.write().unwrap().kv.insert(
        catalog::catalog_key(&schema.name),
        serde_json::to_string(schema).unwrap(),
    );
}

fn put_version(shared: &Shared, s: &TableSchema, pk: i64, ts: u64, row: Option<Vec<Value>>) {
    let key = row::pk_encode(&Value::Int(pk)).unwrap();
    let k = row::version_key(s, row::row_slot(s, &key), &key, ts);
    let v = match row {
        Some(values) => row::encode_row(s, &values).unwrap(),
        None => row::encode_tombstone(),
    };
    let mut batch = crate::store::WriteBatch::default();
    batch.put(k, v);
    ops::batch_write(&shared.store, batch).unwrap();
}

fn row_of(pk: i64, v: &str) -> Vec<Value> {
    vec![Value::Int(pk), Value::Str(v.to_string())]
}

#[test]
fn visible_rows_snapshot_and_tombstones() {
    let shared = shared();
    let s = schema(1, "t");
    put_version(&shared, &s, 1, 5, Some(row_of(1, "v5")));
    put_version(&shared, &s, 1, 7, Some(row_of(1, "v7")));
    put_version(&shared, &s, 1, 9, None); // deleted at ts 9
    put_version(&shared, &s, 2, 6, Some(row_of(2, "b")));

    assert_eq!(
        visible_rows(&shared.store, &s, 5).unwrap(),
        vec![row_of(1, "v5")]
    );
    // ts 7: pk 2 (written at 6) is visible alongside pk 1's v7.
    assert_eq!(
        visible_rows(&shared.store, &s, 7).unwrap(),
        vec![row_of(1, "v7"), row_of(2, "b")]
    );
    assert_eq!(
        visible_rows(&shared.store, &s, 8).unwrap(),
        vec![row_of(1, "v7"), row_of(2, "b")]
    );
    // after the tombstone only pk 2 remains visible.
    assert_eq!(
        visible_rows(&shared.store, &s, 100).unwrap(),
        vec![row_of(2, "b")]
    );
}

#[test]
fn visible_rows_are_ordered_by_pk() {
    let shared = shared();
    let s = schema(1, "t");
    for pk in [3, 1, 2] {
        put_version(&shared, &s, pk, 1, Some(row_of(pk, "x")));
    }
    let rows = visible_rows(&shared.store, &s, 10).unwrap();
    let pks: Vec<i64> = rows
        .iter()
        .map(|r| match r[0] {
            Value::Int(i) => i,
            _ => panic!("pk"),
        })
        .collect();
    assert_eq!(pks, vec![1, 2, 3]);
}

#[tokio::test]
async fn materialize_single_table_reads_catalog() {
    let shared = shared();
    let s = schema(7, "t");
    seed_catalog(&shared, &s);
    put_version(&shared, &s, 1, 1, Some(row_of(1, "a")));
    put_version(&shared, &s, 2, 2, Some(row_of(2, "b")));

    let src = materialize(
        &shared,
        &TableRef::Table {
            name: "t".into(),
            alias: Some("x".into()),
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        },
        5,
        None,
        None,
        &CteScope::default(),
    )
    .await
    .unwrap();
    assert_eq!(src.rows, vec![row_of(1, "a"), row_of(2, "b")]);
    assert_eq!(src.scope.sides.len(), 1);
    assert_eq!(src.scope.sides[0].qualifier, "x"); // alias wins
    assert_eq!(src.scope.row_width(), 2);
    assert_eq!(src.scope.resolve(None, "v"), Some(1));

    let missing = materialize(
        &shared,
        &TableRef::Table {
            name: "nope".into(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        },
        5,
        None,
        None,
        &CteScope::default(),
    )
    .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn materialize_nested_loop_join_with_on() {
    let shared = shared();
    let u = schema(1, "u");
    let o = TableSchema {
        id: 2,
        name: "o".into(),
        columns: vec![ColumnDef {
            name: "uid".into(),
            sql_type: SqlType::Int,
            nullable: false,
            default: None,
        }],
        pk: vec!["uid".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: vec![],
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    };
    seed_catalog(&shared, &u);
    seed_catalog(&shared, &o);
    put_version(&shared, &u, 1, 1, Some(row_of(1, "a")));
    put_version(&shared, &u, 2, 1, Some(row_of(2, "b")));
    put_version(&shared, &o, 1, 1, Some(vec![Value::Int(1)]));
    put_version(&shared, &o, 2, 1, Some(vec![Value::Int(1)]));

    // u.id = o.uid
    let parsed =
        crate::sql::parse::parse_statement("SELECT * FROM u JOIN o ON u.id = o.uid").unwrap();
    let crate::sql::parse::ast::Statement::Select(q) = parsed else {
        panic!("shape")
    };
    let src = materialize(&shared, &q.from, 10, None, None, &CteScope::default())
        .await
        .unwrap();
    assert_eq!(src.rows.len(), 2); // both o-rows match u.id=1
    assert_eq!(src.scope.row_width(), 3);
    assert_eq!(src.scope.resolve(Some("u"), "id"), Some(0));
    assert_eq!(src.scope.resolve(Some("o"), "uid"), Some(2));

    // cross join (no ON) keeps the full product
    let cross = TableRef::Join {
        left: Box::new(TableRef::Table {
            name: "u".into(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        }),
        right: Box::new(TableRef::Table {
            name: "o".into(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        }),
        kind: crate::sql::parse::ast::JoinKind::Cross,
        on: None,
        using: Vec::new(),
    };
    let src = materialize(&shared, &cross, 10, None, None, &CteScope::default())
        .await
        .unwrap();
    assert_eq!(src.rows.len(), 4);
}

#[test]
fn resolve_reports_ambiguity() {
    let s = schema(1, "t");
    let other = TableSchema {
        id: 2,
        name: "t2".into(),
        columns: s.columns.clone(),
        pk: vec!["id".to_string()],
        auto_increment: None,
        engine: Engine::Row,
        indexes: vec![],
        key_model: KeyModel::MySql,
        distribution: None,
        ordered_native: false,
        base_column_count: None,
        checks: Vec::new(),
        foreign_keys: Vec::new(),
        raw_sql: None,
    };
    let scope = FromScope {
        sides: vec![table_side(&s, &None), {
            let mut side = table_side(&other, &None);
            side.offset = 2;
            side
        }],
    };
    // "id" exists in both sides -> ambiguous unqualified.
    let err = scope.resolve_checked(None, "id").unwrap_err();
    assert!(err.msg.contains("ambiguous column 'id'"), "{}", err.msg);
    // qualified resolves.
    assert_eq!(scope.resolve_checked(Some("t2"), "id").unwrap(), 2);
    // unknown in the qualified side.
    assert!(scope.resolve_checked(Some("t"), "zz").is_err());
    assert!(scope.resolve_checked(None, "zz").is_err());
    // alias qualifies: t2 AS b -> b.id resolves into the second side.
    let scope = FromScope {
        sides: vec![table_side(&s, &None), {
            let mut side = table_side(&other, &Some("b".into()));
            side.offset = 2;
            side
        }],
    };
    assert_eq!(scope.resolve_checked(Some("b"), "id").unwrap(), 2);
    assert_eq!(scope.resolve(Some("t2"), "v"), Some(3));
}

// ---------- OUTER JOIN / USING / CROSS (null-extension) ----------

fn join_ref(kind: JoinKind, on: Option<Expr>, using: &[&str]) -> TableRef {
    TableRef::Join {
        left: Box::new(TableRef::Table {
            name: "l".into(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        }),
        right: Box::new(TableRef::Table {
            name: "r".into(),
            alias: None,
            index_hint: crate::sql::parse::ast::IndexHint::Auto,
        }),
        kind,
        on,
        using: using.iter().map(|s| s.to_string()).collect(),
    }
}

/// l(id, v): 1/'a', 2/'b'; r(id, w): 1/'x', 3/'z'.
fn seed_join_sides(shared: &Shared) {
    let l = schema(1, "l");
    let r = schema(2, "r");
    seed_catalog(shared, &l);
    seed_catalog(shared, &r);
    put_version(shared, &l, 1, 1, Some(row_of(1, "a")));
    put_version(shared, &l, 2, 1, Some(row_of(2, "b")));
    put_version(shared, &r, 1, 1, Some(row_of(1, "x")));
    put_version(shared, &r, 3, 1, Some(row_of(3, "z")));
}

async fn join_rows(kind: JoinKind, on: Option<Expr>, using: &[&str]) -> Vec<Vec<Value>> {
    let shared = shared();
    seed_join_sides(&shared);
    materialize(
        &shared,
        &join_ref(kind, on, using),
        2,
        None,
        None,
        &CteScope::default(),
    )
    .await
    .unwrap()
    .rows
}

#[tokio::test]
async fn left_join_null_extends_unmatched_left_rows() {
    // on l.id = r.id: (1,a,1,x) and (2,b,NULL,NULL).
    let on = Some(parse_filter("l.id = r.id"));
    assert_eq!(
        join_rows(JoinKind::Left, on, &[]).await,
        vec![
            vec![vint(1), vs("a"), vint(1), vs("x")],
            vec![vint(2), vs("b"), Value::Null, Value::Null],
        ]
    );
}

/// An OUTER join null-extends the unmatched side, so that side's
/// declared nullability must widen (and its PRI_KEY must go): the wire
/// encoder rejects a NULL cell for a NOT NULL column.
#[tokio::test]
async fn outer_join_widens_nullability_of_the_extended_side() {
    let shared = shared();
    seed_join_sides(&shared);
    let on = Some(parse_filter("l.id = r.id"));
    let scope = materialize(
        &shared,
        &join_ref(JoinKind::Left, on, &[]),
        2,
        None,
        None,
        &CteScope::default(),
    )
    .await
    .unwrap()
    .scope;
    let [l, r] = scope.sides.as_slice() else {
        panic!("two sides");
    };
    // Left side keeps its declared flags (id is the NOT NULL pk).
    assert_eq!(l.nullable, vec![false, true]);
    assert_eq!(l.key_pos, vec![0]);
    // Null-extended right side: everything may be NULL, no key.
    assert_eq!(r.nullable, vec![true, true]);
    assert!(r.key_pos.is_empty());
}

#[tokio::test]
async fn right_join_null_extends_unmatched_right_rows() {
    // on l.id = r.id: (1,a,1,x) and (NULL,NULL,3,z).
    let on = Some(parse_filter("l.id = r.id"));
    assert_eq!(
        join_rows(JoinKind::Right, on, &[]).await,
        vec![
            vec![vint(1), vs("a"), vint(1), vs("x")],
            vec![Value::Null, Value::Null, vint(3), vs("z")],
        ]
    );
}

#[tokio::test]
async fn full_join_keeps_both_sides_unmatched() {
    let on = Some(parse_filter("l.id = r.id"));
    assert_eq!(
        join_rows(JoinKind::Full, on, &[]).await,
        vec![
            vec![vint(1), vs("a"), vint(1), vs("x")],
            vec![vint(2), vs("b"), Value::Null, Value::Null],
            vec![Value::Null, Value::Null, vint(3), vs("z")],
        ]
    );
}

#[tokio::test]
async fn using_compares_named_columns_cell_wise() {
    // USING (id): matches id=1 only; NULL never matches.
    assert_eq!(
        join_rows(JoinKind::Inner, None, &["id"]).await,
        vec![vec![vint(1), vs("a"), vint(1), vs("x")]]
    );
    // LEFT USING keeps l's unmatched row.
    assert_eq!(
        join_rows(JoinKind::Left, None, &["id"]).await,
        vec![
            vec![vint(1), vs("a"), vint(1), vs("x")],
            vec![vint(2), vs("b"), Value::Null, Value::Null],
        ]
    );
}

#[tokio::test]
async fn cross_join_is_full_product() {
    assert_eq!(join_rows(JoinKind::Cross, None, &[]).await.len(), 4);
}

#[tokio::test]
async fn using_unknown_column_fails_with_bad_field() {
    let shared = shared();
    seed_join_sides(&shared);
    let err = materialize(
        &shared,
        &join_ref(JoinKind::Inner, None, &["nope"]),
        2,
        None,
        None,
        &CteScope::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::BadField);
}

fn vint(n: i64) -> Value {
    Value::Int(n)
}

fn vs(s: &str) -> Value {
    Value::Str(s.to_string())
}

/// `a AND b`-style ON conditions parsed from SQL (uses the shared
/// parse pipeline so column refs translate to Col exprs).
fn parse_filter(sql: &str) -> Expr {
    let stmt = crate::sql::parse::parse_statement(&format!("SELECT * FROM l JOIN r ON {sql}"))
        .expect("parse");
    let crate::sql::parse::ast::Statement::Select(q) = stmt else {
        panic!("select");
    };
    let TableRef::Join { on: Some(e), .. } = &q.from else {
        panic!("join with ON");
    };
    e.clone()
}

/// The per-slot interval walk (03-perf-study gap #1) must be isolated:
/// another table's versions -- even with identical pk bytes and slots
/// that interleave in the raw keyspace -- never leak into a scan, and
/// the global pk-order contract survives the interval merge.
#[test]
fn interval_walk_isolates_tables_and_keeps_pk_order() {
    let shared = shared();
    let a = schema(11, "a");
    let b = schema(22, "b");
    // identical pk bytes on both tables; slots hash differently per
    // table id, so the intervals interleave in the raw keyspace.
    for pk in [5i64, 1, 9, 3] {
        put_version(&shared, &a, pk, 2, Some(row_of(pk, "a")));
        put_version(&shared, &b, pk, 2, Some(row_of(pk, "b")));
    }
    let want = |tag: &str| {
        vec![
            row_of(1, tag),
            row_of(3, tag),
            row_of(5, tag),
            row_of(9, tag),
        ]
    };
    assert_eq!(visible_rows(&shared.store, &a, 10).unwrap(), want("a"));
    assert_eq!(visible_rows(&shared.store, &b, 10).unwrap(), want("b"));
    // small store dispatches to the walk; assert the interval path
    // yields the same isolation directly (it is what big stores take)
    for s in [&a, &b] {
        let x = visible_versions_intervals(&shared.store, s, 10, 0, u16::MAX).unwrap();
        let y = visible_versions_walk(&shared.store, s, 10, 0, u16::MAX).unwrap();
        assert_eq!(x, y);
        assert_eq!(x.len(), 4);
    }
    // band scans (scatter-gather unit) stay disjoint and ordered
    let mut seen = 0;
    for band in 0..4u16 {
        let rows =
            visible_rows_between(&shared.store, &a, 10, band * 4096, band * 4096 + 4095).unwrap();
        seen += rows.len();
    }
    assert_eq!(seen, 4);
}

#[test]
fn walk_and_interval_paths_agree() {
    let shared = shared();
    let a = schema(11, "a");
    let b = schema(22, "b"); // noise from another table
    for pk in [7i64, 3, 9] {
        put_version(&shared, &a, pk, 2, Some(row_of(pk, "a")));
    }
    put_version(&shared, &b, 5, 2, Some(row_of(5, "b")));
    // delete + shadowing update for pk 7, both under ts <= read
    put_version(&shared, &a, 3, 4, Some(row_of(3, "later")));
    put_version(&shared, &a, 7, 6, None); // tombstone
    for read_ts in [1u64, 3, 10] {
        for (lo, hi) in [(0u16, u16::MAX), (0, 1), (16383, 16383)] {
            let x = visible_versions_intervals(&shared.store, &a, read_ts, lo, hi).unwrap();
            let y = visible_versions_walk(&shared.store, &a, read_ts, lo, hi).unwrap();
            assert_eq!(x, y, "paths disagree ts={read_ts} band=({lo},{hi})");
        }
    }
}
